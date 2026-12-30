import Foundation

// MARK: - Output Mode & Error Contract (Unified with icloud-for-omarchy)

public enum ICloudOutputMode: Equatable, Sendable {
    case styled
    case json
    case quiet
    case idsOnly
    case count

    public var isMachine: Bool {
        self != .styled
    }

    /// Precedence matching `icloud-for-omarchy`: `--ids-only > --count > --quiet > --json > --styled`.
    public static func resolve(flags: Set<String>, isTTY: Bool) -> ICloudOutputMode {
        if flags.contains("--ids-only") { return .idsOnly }
        if flags.contains("--count") { return .count }
        if flags.contains("--quiet") { return .quiet }
        if flags.contains("--json") { return .json }
        if flags.contains("--styled") { return .styled }
        return isTTY ? .styled : .json
    }
}

public enum ICloudCLIError: Error, LocalizedError, Equatable, Sendable {
    case usage(message: String, hint: String? = nil)
    case confirmationRequired(message: String, hint: String)
    case fdaRequired(app: String, detail: String? = nil)
    case tccDenied(app: String)
    case notFound(message: String, hint: String? = nil)
    case passwordProtected(message: String)
    case executionFailed(message: String, hint: String? = nil)

    public var code: String {
        switch self {
        case .usage, .confirmationRequired: return "usage"
        case .fdaRequired: return "fda_required"
        case .tccDenied: return "tcc_denied"
        case .notFound: return "not_found"
        case .passwordProtected: return "password_protected"
        case .executionFailed: return "error"
        }
    }

    public var exitCode: Int32 {
        switch self {
        case .confirmationRequired: return 2
        default: return 1
        }
    }

    public var message: String {
        switch self {
        case .usage(let msg, _):
            return msg
        case .confirmationRequired(let msg, _):
            return msg
        case .fdaRequired(let app, let detail):
            if let detail, !detail.isEmpty {
                return "Cannot read the \(app) database (Full Disk Access required): \(detail)"
            }
            return "Cannot read the \(app) database (Full Disk Access required)."
        case .tccDenied(let app):
            return "\(app) access denied by macOS TCC."
        case .notFound(let msg, _):
            return msg
        case .passwordProtected(let msg):
            return msg
        case .executionFailed(let msg, _):
            return msg
        }
    }

    public var hint: String? {
        switch self {
        case .usage(_, let hint), .notFound(_, let hint), .executionFailed(_, let hint):
            return hint
        case .confirmationRequired(_, let hint):
            return hint
        case .fdaRequired:
            return "Grant Full Disk Access ONLY to Ghost.app/Contents/Helpers/icloud in System Settings > Privacy & Security, then run: icloud doctor"
        case .tccDenied(let app):
            return "Grant \(app) access to Ghost.app/Contents/Helpers/icloud in System Settings > Privacy & Security, then run: icloud doctor"
        case .passwordProtected:
            return "Unlock the note in Apple Notes first."
        }
    }

    public var errorDescription: String? { message }

    public static func fromStoreError(_ error: AppleStoreError, app: String, listCommand: String) -> ICloudCLIError {
        switch error {
        case .databaseOpenFailed(let detail):
            return .fdaRequired(app: app, detail: detail)
        case .databaseNotFound(let path):
            let lower = path.lowercased()
            if lower.contains("/library/mail")
                || lower.contains("/library/messages")
                || lower.contains("group.com.apple.notes") {
                return .fdaRequired(app: app, detail: "database unavailable at \(path)")
            }
            return .notFound(message: "Apple \(app) database not found at \(path).", hint: "Try: icloud doctor")
        case .notFound(let msg):
            return .notFound(message: msg, hint: "Try: \(listCommand)")
        case .passwordProtected:
            return .passwordProtected(message: "Note is password-protected.")
        case .keyUnavailable(let msg):
            return .executionFailed(message: msg, hint: "Run it again and choose Allow when macOS asks about \"Signal Safe Storage\"")
        case .queryFailed(let msg), .invalidGzip(let msg), .invalidProtobuf(let msg):
            return .executionFailed(message: msg, hint: "Try: icloud doctor")
        case .decompressionLimitExceeded(let limit):
            return .executionFailed(message: "Decompressed note exceeded limit (\(limit) bytes).", hint: nil)
        }
    }
}

public struct ICloudSuccessEnvelope<T: Encodable>: Encodable {
    public let ok: Bool
    public let data: T
    public let summary: String

    public init(data: T, summary: String) {
        self.ok = true
        self.data = data
        self.summary = summary
    }
}

public struct ICloudErrorPayload: Codable, Equatable, Sendable {
    public let code: String
    public let message: String
    public let hint: String?

    public init(code: String, message: String, hint: String? = nil) {
        self.code = code
        self.message = message
        self.hint = hint
    }
}

public struct ICloudErrorEnvelope: Codable, Equatable, Sendable {
    public let ok: Bool
    public let error: ICloudErrorPayload

    public init(error: ICloudErrorPayload) {
        self.ok = false
        self.error = error
    }
}

public enum ICloudFormatter {
    public static let defaultListLimit = 15
    public static let maxSnippetChars = 240
    public static let maxShowBodyChars = 12_000

    public static func encodeJSON<T: Encodable>(_ value: T, pretty: Bool = true) throws -> String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = pretty ? [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes] : [.sortedKeys, .withoutEscapingSlashes]
        let data = try encoder.encode(value)
        return String(decoding: data, as: UTF8.self)
    }

    public static func formatSuccess<T: Encodable>(
        data: T,
        summary: String,
        ids: [String]? = nil,
        count: Int? = nil,
        mode: ICloudOutputMode,
        styled: () -> String
    ) throws -> String {
        switch mode {
        case .idsOnly:
            if let ids {
                return ids.joined(separator: "\n")
            }
            return try encodeJSON(data, pretty: true)
        case .count:
            if let count {
                return "\(count)"
            }
            return "1"
        case .quiet:
            return try encodeJSON(data, pretty: true)
        case .json:
            return try encodeJSON(ICloudSuccessEnvelope(data: data, summary: summary), pretty: true)
        case .styled:
            return styled()
        }
    }

    public static func formatError(_ error: ICloudCLIError, machine: Bool) -> String {
        if machine {
            let env = ICloudErrorEnvelope(
                error: ICloudErrorPayload(code: error.code, message: error.message, hint: error.hint)
            )
            if let encoded = try? encodeJSON(env, pretty: false) {
                return encoded
            }
        }
        if let hint = error.hint, !hint.isEmpty {
            return "error: \(error.message)\nhint: \(hint)"
        }
        return "error: \(error.message)"
    }

    public static func clipSnippet(_ raw: String?, limit: Int = maxSnippetChars) -> String? {
        guard let raw else { return nil }
        let collapsed = raw
            .split(whereSeparator: { $0.isWhitespace || $0.isNewline })
            .joined(separator: " ")
        guard !collapsed.isEmpty else { return nil }
        if collapsed.count <= limit {
            return collapsed
        }
        let prefixCount = max(1, limit - 3)
        return String(collapsed.prefix(prefixCount)) + "..."
    }

    public static func boundBody(_ raw: String, limit: Int = maxShowBodyChars) -> String {
        guard raw.count > limit else { return raw }
        return String(raw.prefix(limit)) + "\n\n[truncated: showing \(limit) of \(raw.count) chars]"
    }

    public static func listSummary(count: Int, singular: String, plural: String? = nil, limit: Int? = nil) -> String {
        if count == 0 {
            return "No matches (0)."
        }
        let word = count == 1 ? singular : (plural ?? "\(singular)s")
        if let limit, count >= limit {
            return "showing \(count) \(word) (limit \(limit); pass --limit N for more)"
        }
        return "showing \(count) \(word)"
    }
}

// MARK: - Argument Parser (Global flags accepted at any position)

public struct ICloudParsedArgs: Equatable, Sendable {
    public let positionals: [String]
    public let flags: Set<String>
    public let options: [String: String]

    public static let defaultValueOptions: Set<String> = [
        "--limit", "--mailbox",
        "--to", "--subject", "--body", "--message", "-m",
        "--chat", "--before", "--text",
        "--range", "--days", "--from", "--title", "--start", "--end", "--calendar", "--location", "--notes",
        "--list", "--due", "--due-before", "--due-after", "--priority",
        "--folder",
    ]

    public init(positionals: [String], flags: Set<String>, options: [String: String]) {
        self.positionals = positionals
        self.flags = flags
        self.options = options
    }

    public static let globalFlags: Set<String> = [
        "--json", "--quiet", "--styled", "--ids-only", "--count", "--help", "-h",
    ]

    public func validateAllowed(
        flags allowedFlags: Set<String> = [],
        options allowedOptions: Set<String> = [],
        command: String,
        helpCommand: String
    ) throws {
        let validFlags = Self.globalFlags.union(allowedFlags)
        if let badFlag = flags.sorted().first(where: { !validFlags.contains($0) }) {
            let hintList = (allowedFlags.union(allowedOptions)).sorted().joined(separator: ", ")
            let hint = hintList.isEmpty
                ? "Try: \(helpCommand)"
                : "Supported flags for '\(command)': \(hintList). Run: \(helpCommand)"
            throw ICloudCLIError.usage(
                message: "Unsupported flag '\(badFlag)' for '\(command)'.",
                hint: hint
            )
        }
        if let badOpt = options.keys.sorted().first(where: { !allowedOptions.contains($0) }) {
            let hintList = (allowedFlags.union(allowedOptions)).sorted().joined(separator: ", ")
            let hint = hintList.isEmpty
                ? "Try: \(helpCommand)"
                : "Supported flags for '\(command)': \(hintList). Run: \(helpCommand)"
            throw ICloudCLIError.usage(
                message: "Unsupported option '\(badOpt)' for '\(command)'.",
                hint: hint
            )
        }
    }

    public func outputMode(isTTY: Bool) -> ICloudOutputMode {
        ICloudOutputMode.resolve(flags: flags, isTTY: isTTY)
    }

    public var hasYes: Bool { flags.contains("--yes") || flags.contains("-y") }
    public var isDryRun: Bool { flags.contains("--dry-run") }
    public var isHelp: Bool { flags.contains("--help") || flags.contains("-h") }

    public var messageText: String? {
        options["--message"] ?? options["-m"] ?? options["--body"] ?? options["--text"]
    }

    public func intOption(_ key: String, default fallback: Int, min lower: Int = 1, max upper: Int = 200) -> Int {
        guard let raw = options[key], let val = Int(raw) else { return fallback }
        return Swift.max(lower, Swift.min(val, upper))
    }

    public static func parse(_ rawArgs: [String], valueOptions: Set<String> = defaultValueOptions) -> ICloudParsedArgs {
        var positionals: [String] = []
        var flags: Set<String> = []
        var options: [String: String] = [:]
        var i = 0
        var afterDashDash = false

        while i < rawArgs.count {
            let arg = rawArgs[i]
            if !afterDashDash && arg == "--" {
                afterDashDash = true
                i += 1
                continue
            }
            if !afterDashDash && arg.hasPrefix("--") {
                if let eq = arg.firstIndex(of: "=") {
                    let key = String(arg[..<eq])
                    let val = String(arg[arg.index(after: eq)...])
                    options[key] = val
                } else if valueOptions.contains(arg), i + 1 < rawArgs.count {
                    options[arg] = rawArgs[i + 1]
                    i += 1
                } else {
                    flags.insert(arg)
                }
            } else if !afterDashDash && arg == "-h" {
                flags.insert("--help")
            } else if !afterDashDash && arg == "-y" {
                flags.insert("--yes")
            } else if !afterDashDash && arg == "-m" {
                if i + 1 < rawArgs.count {
                    options["--message"] = rawArgs[i + 1]
                    i += 1
                } else {
                    flags.insert("-m")
                }
            } else {
                positionals.append(arg)
            }
            i += 1
        }
        return ICloudParsedArgs(positionals: positionals, flags: flags, options: options)
    }
}

// MARK: - Date / Window Parsing (Aligned with icloud-for-omarchy DAY / WHEN grammar)

public enum ICloudDateParser {
    public struct ParsedWhen: Equatable, Sendable {
        public let date: Date
        public let isAllDay: Bool
    }

    /// Parses `today`, `tomorrow`, `yesterday`, `+N`, `-N`, `YYYY-MM-DD`, `DAY HH:MM`, `HH:MM`, or RFC 3339.
    public static func parseWhen(
        _ raw: String,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> ParsedWhen? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }

        // 1. RFC 3339 / ISO-8601 full timestamp
        let fFrac = ISO8601DateFormatter()
        fFrac.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let d = fFrac.date(from: trimmed) {
            return ParsedWhen(date: d, isAllDay: false)
        }
        let fFull = ISO8601DateFormatter()
        fFull.formatOptions = [.withInternetDateTime]
        if let d = fFull.date(from: trimmed) {
            return ParsedWhen(date: d, isAllDay: false)
        }

        // 2. Split into DAY [HH:MM] or standalone HH:MM
        let parts = trimmed.split(whereSeparator: { $0.isWhitespace }).map(String.init)
        if parts.count == 1 {
            if let time = parseClockTime(parts[0]) {
                let start = calendar.startOfDay(for: now)
                guard let dt = calendar.date(bySettingHour: time.hour, minute: time.minute, second: 0, of: start) else {
                    return nil
                }
                return ParsedWhen(date: dt, isAllDay: false)
            }
            if let dayStart = parseDay(parts[0], now: now, calendar: calendar) {
                return ParsedWhen(date: dayStart, isAllDay: true)
            }
            return nil
        }

        if parts.count == 2,
           let dayStart = parseDay(parts[0], now: now, calendar: calendar),
           let time = parseClockTime(parts[1]),
           let dt = calendar.date(bySettingHour: time.hour, minute: time.minute, second: 0, of: dayStart) {
            return ParsedWhen(date: dt, isAllDay: false)
        }

        return nil
    }

    public static func parseDay(_ raw: String, now: Date = Date(), calendar: Calendar = .current) -> Date? {
        let low = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let today = calendar.startOfDay(for: now)
        switch low {
        case "today":
            return today
        case "tomorrow":
            return calendar.date(byAdding: .day, value: 1, to: today)
        case "yesterday":
            return calendar.date(byAdding: .day, value: -1, to: today)
        default:
            break
        }
        if (low.hasPrefix("+") || low.hasPrefix("-")), let offset = Int(low) {
            return calendar.date(byAdding: .day, value: offset, to: today)
        }
        let segs = low.split(separator: "-")
        if segs.count == 3,
           segs[0].count == 4, segs[1].count == 2, segs[2].count == 2,
           let year = Int(segs[0]), let month = Int(segs[1]), let day = Int(segs[2]),
           (1...12).contains(month), (1...31).contains(day) {
            var comps = DateComponents()
            comps.calendar = calendar
            comps.timeZone = calendar.timeZone
            comps.year = year
            comps.month = month
            comps.day = day
            comps.hour = 0
            comps.minute = 0
            comps.second = 0
            return calendar.date(from: comps)
        }
        return nil
    }

    public static func parseClockTime(_ raw: String) -> (hour: Int, minute: Int)? {
        let segs = raw.split(separator: ":")
        guard segs.count == 2,
              let hour = Int(segs[0]), let minute = Int(segs[1]),
              (0...23).contains(hour), (0...59).contains(minute)
        else {
            return nil
        }
        return (hour, minute)
    }

    public static func formatRFC3339Local(_ date: Date, timeZone: TimeZone = .current) -> String {
        let formatter = ISO8601DateFormatter()
        formatter.timeZone = timeZone
        formatter.formatOptions = [.withInternetDateTime]
        return formatter.string(from: date)
    }

    public static func formatDateOnly(_ date: Date, calendar: Calendar = .current) -> String {
        let comps = calendar.dateComponents([.year, .month, .day], from: date)
        return String(format: "%04d-%02d-%02d", comps.year ?? 1970, comps.month ?? 1, comps.day ?? 1)
    }

    public static func formatReminderDue(_ date: Date, allDay: Bool, calendar: Calendar = .current) -> String {
        let comps = calendar.dateComponents([.year, .month, .day, .hour, .minute], from: date)
        let day = String(format: "%04d-%02d-%02d", comps.year ?? 1970, comps.month ?? 1, comps.day ?? 1)
        if allDay {
            return day
        }
        return String(format: "%@ %02d:%02d", day, comps.hour ?? 0, comps.minute ?? 0)
    }

    /// Converts an all-day start date and optional exclusive end date (`YYYY-MM-DD`, matching `icloud-for-omarchy`)
    /// into both the canonical exclusive end date and EventKit's inclusive `EKEvent.endDate`.
    public static func resolveAllDayBounds(
        start: Date,
        exclusiveEnd: Date?,
        calendar: Calendar = .current
    ) -> (exclusiveEnd: Date, eventKitInclusiveEnd: Date) {
        let startDay = calendar.startOfDay(for: start)
        let defaultExclusive = calendar.date(byAdding: .day, value: 1, to: startDay) ?? startDay.addingTimeInterval(86_400)
        let resolvedExclusive: Date
        if let exclusiveEnd {
            let endDay = calendar.startOfDay(for: exclusiveEnd)
            resolvedExclusive = endDay > startDay ? endDay : defaultExclusive
        } else {
            resolvedExclusive = defaultExclusive
        }
        let minusOneSec = calendar.date(byAdding: .second, value: -1, to: resolvedExclusive) ?? startDay
        let inclusiveEnd = max(startDay, minusOneSec)
        return (exclusiveEnd: resolvedExclusive, eventKitInclusiveEnd: inclusiveEnd)
    }

    /// Converts EventKit's inclusive all-day `EKEvent.endDate` back to the canonical exclusive end date (`YYYY-MM-DD`).
    public static func exclusiveAllDayEnd(fromEventKitEnd inclusiveEnd: Date, calendar: Calendar = .current) -> Date {
        let endStartOfDay = calendar.startOfDay(for: inclusiveEnd)
        return calendar.date(byAdding: .day, value: 1, to: endStartOfDay) ?? inclusiveEnd.addingTimeInterval(86_400)
    }
}

// MARK: - Unified Mail DTOs

public struct ICloudMailAddress: Codable, Equatable, Sendable {
    public let name: String
    public let email: String

    public init(name: String, email: String) {
        self.name = name
        self.email = email
    }
}

public struct ICloudMailSummary: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let subject: String
    public let folder: String
    public let snippet: String?
    public let from: ICloudMailAddress?
    public let messageCount: Int
    public let unread: Bool
    public let flagged: Bool
    public let lastAt: Int64?
    public let deepLink: String?

    enum CodingKeys: String, CodingKey {
        case id, subject, folder, snippet, from, unread, flagged
        case messageCount = "message_count"
        case lastAt = "last_at"
        case deepLink = "deep_link"
    }

    public init(
        id: String,
        subject: String,
        folder: String,
        snippet: String?,
        from: ICloudMailAddress?,
        messageCount: Int = 1,
        unread: Bool,
        flagged: Bool,
        lastAt: Int64?,
        deepLink: String?
    ) {
        self.id = id
        self.subject = subject
        self.folder = folder
        self.snippet = snippet
        self.from = from
        self.messageCount = messageCount
        self.unread = unread
        self.flagged = flagged
        self.lastAt = lastAt
        self.deepLink = deepLink
    }

    public static func stripAngleBrackets(_ raw: String) -> String {
        var s = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if s.hasPrefix("<") { s.removeFirst() }
        if s.hasSuffix(">") { s.removeLast() }
        return s.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    public static func canonicalID(rowID: Int64, messageID: String?) -> String {
        if let raw = messageID {
            let bare = stripAngleBrackets(raw)
            if !bare.isEmpty && bare.contains("@") {
                return bare
            }
        }
        return String(rowID)
    }

    public static func normalizeFolder(_ rawMailboxURL: String?) -> String {
        guard let raw = rawMailboxURL?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty else {
            return "inbox"
        }
        let decoded = raw.removingPercentEncoding ?? raw
        let tail = decoded.split(separator: "/").last.map(String.init) ?? decoded
        let low = tail.lowercased()
        if low == "inbox" || decoded.lowercased().contains("/inbox") { return "inbox" }
        if low == "archive" || low == "archived" || low == "all mail" { return "archive" }
        if low.contains("sent") { return "sent" }
        if low.contains("draft") { return "drafts" }
        if low.contains("trash") || low.contains("deleted") { return "trash" }
        if low.contains("junk") || low.contains("spam") { return "junk" }
        return low
    }

    public static func from(_ msg: AppleMailMessage) -> ICloudMailSummary {
        let fromAddr: ICloudMailAddress?
        if let email = msg.senderAddress, !email.isEmpty {
            fromAddr = ICloudMailAddress(name: msg.senderName ?? "", email: email)
        } else if let name = msg.senderName, !name.isEmpty {
            fromAddr = ICloudMailAddress(name: name, email: "")
        } else {
            fromAddr = nil
        }
        return ICloudMailSummary(
            id: canonicalID(rowID: msg.rowID, messageID: msg.messageID),
            subject: msg.subject,
            folder: normalizeFolder(msg.mailbox),
            snippet: ICloudFormatter.clipSnippet(msg.summary),
            from: fromAddr,
            messageCount: 1,
            unread: !msg.isRead,
            flagged: msg.isFlagged,
            lastAt: msg.receivedAtMs,
            deepLink: msg.deepLink
        )
    }
}

public struct ICloudMailMessageBody: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let threadID: String
    public let from: ICloudMailAddress?
    public let to: [ICloudMailAddress]
    public let subject: String
    public let date: Int64?
    public let text: String
    public let messageID: String?

    enum CodingKeys: String, CodingKey {
        case id, from, to, subject, date, text
        case threadID = "thread_id"
        case messageID = "message_id"
    }

    public init(
        id: String,
        threadID: String,
        from: ICloudMailAddress?,
        to: [ICloudMailAddress],
        subject: String,
        date: Int64?,
        text: String,
        messageID: String?
    ) {
        self.id = id
        self.threadID = threadID
        self.from = from
        self.to = to
        self.subject = subject
        self.date = date
        self.text = text
        self.messageID = messageID
    }
}

public struct ICloudMailShow: Codable, Equatable, Sendable {
    public let thread: ICloudMailSummary
    public let messages: [ICloudMailMessageBody]

    public init(thread: ICloudMailSummary, messages: [ICloudMailMessageBody]) {
        self.thread = thread
        self.messages = messages
    }

    public static func from(_ detail: AppleMailMessageDetail) -> ICloudMailShow {
        let thread = ICloudMailSummary.from(detail.message)
        let toAddrs: [ICloudMailAddress] = {
            guard let rawTo = detail.headers["to"], !rawTo.isEmpty else { return [] }
            return rawTo.split(separator: ",").compactMap { part in
                let trimmed = part.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !trimmed.isEmpty else { return nil }
                if let lt = trimmed.firstIndex(of: "<"), let gt = trimmed.firstIndex(of: ">"), lt < gt {
                    let name = String(trimmed[..<lt]).trimmingCharacters(in: CharacterSet(charactersIn: " \""))
                    let email = String(trimmed[trimmed.index(after: lt)..<gt]).trimmingCharacters(in: .whitespaces)
                    return ICloudMailAddress(name: name, email: email)
                }
                return ICloudMailAddress(name: "", email: trimmed)
            }
        }()
        let item = ICloudMailMessageBody(
            id: String(detail.message.rowID),
            threadID: thread.id,
            from: thread.from,
            to: toAddrs,
            subject: detail.message.subject,
            date: detail.message.receivedAtMs,
            text: ICloudFormatter.boundBody(detail.body),
            messageID: detail.message.messageID
        )
        return ICloudMailShow(thread: thread, messages: [item])
    }
}

public struct ICloudMailDraftResult: Codable, Equatable, Sendable {
    public let id: String
    public let to: [ICloudMailAddress]
    public let subject: String
    public let text: String
    public let updatedAt: Int64

    enum CodingKeys: String, CodingKey {
        case id, to, subject, text
        case updatedAt = "updated_at"
    }

    public init(id: String, to: [ICloudMailAddress], subject: String, text: String, updatedAt: Int64) {
        self.id = id
        self.to = to
        self.subject = subject
        self.text = text
        self.updatedAt = updatedAt
    }
}

public struct ICloudBatchFailure: Codable, Equatable, Sendable {
    public let id: String
    public let error: ICloudErrorPayload

    public init(id: String, error: ICloudErrorPayload) {
        self.id = id
        self.error = error
    }
}

public struct ICloudBatchResult: Codable, Equatable, Sendable {
    public let done: [String]
    public let failed: [ICloudBatchFailure]

    public init(done: [String], failed: [ICloudBatchFailure]) {
        self.done = done
        self.failed = failed
    }
}

// MARK: - Unified Calendar DTOs

public struct ICloudCalendarEvent: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let calendarID: String
    public let calendar: String
    public let title: String
    public let start: String
    public let end: String
    public let allDay: Bool
    public let location: String?
    public let notes: String?
    public let recurring: Bool
    public let deepLink: String?

    enum CodingKeys: String, CodingKey {
        case id, calendar, title, start, end, location, notes, recurring
        case calendarID = "calendar_id"
        case allDay = "all_day"
        case deepLink = "deep_link"
    }

    public init(
        id: String,
        calendarID: String,
        calendar: String,
        title: String,
        start: String,
        end: String,
        allDay: Bool,
        location: String?,
        notes: String?,
        recurring: Bool,
        deepLink: String?
    ) {
        self.id = id
        self.calendarID = calendarID
        self.calendar = calendar
        self.title = title
        self.start = start
        self.end = end
        self.allDay = allDay
        self.location = location
        self.notes = notes
        self.recurring = recurring
        self.deepLink = deepLink
    }
}

public struct ICloudCalendarAddResult: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let calendar: String
    public let title: String
    public let start: String
    public let end: String
    public let allDay: Bool
    public let deepLink: String?

    enum CodingKeys: String, CodingKey {
        case id, calendar, title, start, end
        case allDay = "all_day"
        case deepLink = "deep_link"
    }

    public init(
        id: String,
        calendar: String,
        title: String,
        start: String,
        end: String,
        allDay: Bool,
        deepLink: String?
    ) {
        self.id = id
        self.calendar = calendar
        self.title = title
        self.start = start
        self.end = end
        self.allDay = allDay
        self.deepLink = deepLink
    }
}

// MARK: - Unified Reminders DTOs

public struct ICloudReminderItem: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let title: String
    public let list: String
    public let due: String?
    public let dueAt: Int64?
    public let allDay: Bool
    public let priority: String?
    public let notes: String?
    public let done: Bool
    public let deepLink: String?

    enum CodingKeys: String, CodingKey {
        case id, title, list, due, priority, notes, done
        case dueAt = "due_at"
        case allDay = "all_day"
        case deepLink = "deep_link"
    }

    public init(
        id: String,
        title: String,
        list: String,
        due: String?,
        dueAt: Int64?,
        allDay: Bool,
        priority: String?,
        notes: String?,
        done: Bool,
        deepLink: String?
    ) {
        self.id = id
        self.title = title
        self.list = list
        self.due = due
        self.dueAt = dueAt
        self.allDay = allDay
        self.priority = priority
        self.notes = notes
        self.done = done
        self.deepLink = deepLink
    }

    public static func priorityString(from ekPriority: Int) -> String? {
        switch ekPriority {
        case 1...4: return "high"
        case 5: return "medium"
        case 6...9: return "low"
        default: return nil
        }
    }

    public static func ekPriority(from raw: String) -> Int? {
        let low = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        switch low {
        case "high": return 1
        case "medium": return 5
        case "low": return 9
        case "none": return 0
        default:
            if let num = Int(low), (0...9).contains(num) {
                return num
            }
            return nil
        }
    }
}

public struct ICloudReminderWriteResult: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let title: String
    public let list: String
    public let done: Bool
    public let changed: Bool
    public let deepLink: String?

    enum CodingKeys: String, CodingKey {
        case id, title, list, done, changed
        case deepLink = "deep_link"
    }

    public init(id: String, title: String, list: String, done: Bool, changed: Bool, deepLink: String?) {
        self.id = id
        self.title = title
        self.list = list
        self.done = done
        self.changed = changed
        self.deepLink = deepLink
    }
}

// MARK: - Unified Notes DTOs

public struct ICloudNoteItem: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let title: String
    public let folder: String?
    public let snippet: String?
    public let modifiedMs: Int64?
    public let locked: Bool
    public let deepLink: String?

    enum CodingKeys: String, CodingKey {
        case id, title, folder, snippet, locked
        case modifiedMs = "modified_ms"
        case deepLink = "deep_link"
    }

    public init(
        id: String,
        title: String,
        folder: String?,
        snippet: String?,
        modifiedMs: Int64?,
        locked: Bool,
        deepLink: String?
    ) {
        self.id = id
        self.title = title
        self.folder = folder
        self.snippet = snippet
        self.modifiedMs = modifiedMs
        self.locked = locked
        self.deepLink = deepLink
    }

    public static func from(_ summary: AppleNoteSummary) -> ICloudNoteItem {
        ICloudNoteItem(
            id: summary.identifier,
            title: summary.title,
            folder: summary.folder,
            snippet: ICloudFormatter.clipSnippet(summary.snippet),
            modifiedMs: summary.modifiedAtMs,
            locked: summary.isPasswordProtected,
            deepLink: summary.deepLink
        )
    }
}

public struct ICloudNoteShow: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let title: String
    public let folder: String?
    public let snippet: String?
    public let modifiedMs: Int64?
    public let body: String
    public let deepLink: String?

    enum CodingKeys: String, CodingKey {
        case id, title, folder, snippet, body
        case modifiedMs = "modified_ms"
        case deepLink = "deep_link"
    }

    public init(
        id: String,
        title: String,
        folder: String?,
        snippet: String?,
        modifiedMs: Int64?,
        body: String,
        deepLink: String?
    ) {
        self.id = id
        self.title = title
        self.folder = folder
        self.snippet = snippet
        self.modifiedMs = modifiedMs
        self.body = body
        self.deepLink = deepLink
    }

    public static func from(_ detail: AppleNoteDetail) -> ICloudNoteShow {
        ICloudNoteShow(
            id: detail.summary.identifier,
            title: detail.summary.title,
            folder: detail.summary.folder,
            snippet: ICloudFormatter.clipSnippet(detail.summary.snippet),
            modifiedMs: detail.summary.modifiedAtMs,
            body: ICloudFormatter.boundBody(detail.body),
            deepLink: detail.summary.deepLink
        )
    }
}

public struct ICloudNoteAddResult: Codable, Equatable, Sendable, Identifiable {
    public let action: String
    public let id: String
    public let title: String
    public let folder: String

    public init(action: String = "new", id: String, title: String, folder: String) {
        self.action = action
        self.id = id
        self.title = title
        self.folder = folder
    }
}

// MARK: - Unified Contacts DTOs

public struct ICloudContactPhone: Codable, Equatable, Sendable {
    public let label: String
    public let value: String

    public init(label: String, value: String) {
        self.label = label
        self.value = value
    }
}

public struct ICloudContactItem: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let name: String
    public let first: String
    public let last: String
    public let company: String?
    public let emails: [String]
    public let phones: [ICloudContactPhone]

    public init(
        id: String,
        name: String,
        first: String,
        last: String,
        company: String?,
        emails: [String],
        phones: [ICloudContactPhone]
    ) {
        self.id = id
        self.name = name
        self.first = first
        self.last = last
        self.company = company
        self.emails = emails
        self.phones = phones
    }
}

// MARK: - Unified Messages DTOs (macOS-native)

public struct ICloudMessageChat: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let chatIdentifier: String
    public let name: String
    public let service: String
    public let isGroup: Bool
    public let participants: [String]
    public let lastMessage: String?
    public let lastAt: Int64?
    public let fromMe: Bool
    public let unreadCount: Int
    public let deepLink: String?

    enum CodingKeys: String, CodingKey {
        case id, name, service, participants
        case chatIdentifier = "chat_identifier"
        case isGroup = "is_group"
        case lastMessage = "last_message"
        case lastAt = "last_at"
        case fromMe = "from_me"
        case unreadCount = "unread_count"
        case deepLink = "deep_link"
    }

    public init(
        id: String,
        chatIdentifier: String,
        name: String,
        service: String,
        isGroup: Bool,
        participants: [String],
        lastMessage: String?,
        lastAt: Int64?,
        fromMe: Bool,
        unreadCount: Int,
        deepLink: String?
    ) {
        self.id = id
        self.chatIdentifier = chatIdentifier
        self.name = name
        self.service = service
        self.isGroup = isGroup
        self.participants = participants
        self.lastMessage = lastMessage
        self.lastAt = lastAt
        self.fromMe = fromMe
        self.unreadCount = unreadCount
        self.deepLink = deepLink
    }

    public static func from(_ chat: AppleMessageChat) -> ICloudMessageChat {
        ICloudMessageChat(
            id: chat.guid,
            chatIdentifier: chat.chatIdentifier,
            name: chat.displayName,
            service: chat.serviceName,
            isGroup: chat.isGroup,
            participants: chat.participants,
            lastMessage: ICloudFormatter.clipSnippet(chat.lastMessageText),
            lastAt: chat.lastMessageAtMs,
            fromMe: chat.lastMessageFromMe,
            unreadCount: chat.unreadCount,
            deepLink: chat.deepLink
        )
    }
}

public struct ICloudMessageItem: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let chatID: String
    public let chatIdentifier: String
    public let sender: String
    public let fromMe: Bool
    public let unread: Bool
    public let at: Int64?
    public let service: String
    public let text: String
    public let deepLink: String?

    enum CodingKeys: String, CodingKey {
        case id, sender, unread, at, service, text
        case chatID = "chat_id"
        case chatIdentifier = "chat_identifier"
        case fromMe = "from_me"
        case deepLink = "deep_link"
    }

    public init(
        id: String,
        chatID: String,
        chatIdentifier: String,
        sender: String,
        fromMe: Bool,
        unread: Bool,
        at: Int64?,
        service: String,
        text: String,
        deepLink: String?
    ) {
        self.id = id
        self.chatID = chatID
        self.chatIdentifier = chatIdentifier
        self.sender = sender
        self.fromMe = fromMe
        self.unread = unread
        self.at = at
        self.service = service
        self.text = text
        self.deepLink = deepLink
    }

    public static func from(_ item: AppleMessageItem) -> ICloudMessageItem {
        ICloudMessageItem(
            id: String(item.rowID),
            chatID: item.chatGUID,
            chatIdentifier: item.chatIdentifier,
            sender: item.sender,
            fromMe: item.isFromMe,
            unread: !item.isRead,
            at: item.sentAtMs,
            service: item.serviceName,
            text: item.text,
            deepLink: item.deepLink
        )
    }
}

public struct ICloudMessageSendResult: Codable, Equatable, Sendable {
    public let sent: Bool
    public let to: String
    public let text: String

    public init(sent: Bool = true, to: String, text: String) {
        self.sent = sent
        self.to = to
        self.text = text
    }
}

// MARK: - Open, Auth & Dry-Run DTOs

public struct ICloudOpenResult: Codable, Equatable, Sendable {
    public let id: String
    public let url: String
    public let opened: Bool

    public init(id: String, url: String, opened: Bool = true) {
        self.id = id
        self.url = url
        self.opened = opened
    }
}

public struct ICloudAuthStatus: Codable, Equatable, Sendable {
    public let signedIn: Bool
    public let mode: String
    public let fullDiskAccess: String
    public let mailDatabaseReadable: Bool
    public let notesDatabaseReadable: Bool
    public let messagesDatabaseReadable: Bool
    public let whatsappDatabaseReadable: Bool
    public let signalDatabaseReadable: Bool
    public let calendar: String
    public let reminders: String
    public let contacts: String

    enum CodingKeys: String, CodingKey {
        case mode, calendar, reminders, contacts
        case signedIn = "signed_in"
        case fullDiskAccess = "full_disk_access"
        case mailDatabaseReadable = "mail_database_readable"
        case notesDatabaseReadable = "notes_database_readable"
        case messagesDatabaseReadable = "messages_database_readable"
        case whatsappDatabaseReadable = "whatsapp_database_readable"
        case signalDatabaseReadable = "signal_database_readable"
    }

    public init(
        signedIn: Bool,
        mode: String = "macos_local",
        fullDiskAccess: String,
        mailDatabaseReadable: Bool,
        notesDatabaseReadable: Bool,
        messagesDatabaseReadable: Bool,
        whatsappDatabaseReadable: Bool = false,
        signalDatabaseReadable: Bool = false,
        calendar: String,
        reminders: String,
        contacts: String
    ) {
        self.signedIn = signedIn
        self.mode = mode
        self.fullDiskAccess = fullDiskAccess
        self.mailDatabaseReadable = mailDatabaseReadable
        self.notesDatabaseReadable = notesDatabaseReadable
        self.messagesDatabaseReadable = messagesDatabaseReadable
        self.whatsappDatabaseReadable = whatsappDatabaseReadable
        self.signalDatabaseReadable = signalDatabaseReadable
        self.calendar = calendar
        self.reminders = reminders
        self.contacts = contacts
    }
}

public struct ICloudDryRunMailEdit: Codable, Equatable, Sendable {
    public let dryRun: Bool
    public let ids: [String]
    public let mailbox: String?
    public let read: Bool?

    enum CodingKeys: String, CodingKey {
        case ids, mailbox, read
        case dryRun = "dry_run"
    }

    public init(ids: [String], mailbox: String?, read: Bool?) {
        self.dryRun = true
        self.ids = ids
        self.mailbox = mailbox
        self.read = read
    }
}

public struct ICloudDryRunMailDelete: Codable, Equatable, Sendable {
    public let dryRun: Bool
    public let ids: [String]

    enum CodingKeys: String, CodingKey {
        case ids
        case dryRun = "dry_run"
    }

    public init(ids: [String]) {
        self.dryRun = true
        self.ids = ids
    }
}

public struct ICloudDryRunMailDraft: Codable, Equatable, Sendable {
    public let dryRun: Bool
    public let to: String
    public let subject: String
    public let text: String

    enum CodingKeys: String, CodingKey {
        case to, subject, text
        case dryRun = "dry_run"
    }

    public init(to: String, subject: String, text: String) {
        self.dryRun = true
        self.to = to
        self.subject = subject
        self.text = text
    }
}

public struct ICloudDryRunMessageSend: Codable, Equatable, Sendable {
    public let dryRun: Bool
    public let to: String
    public let text: String

    enum CodingKeys: String, CodingKey {
        case to, text
        case dryRun = "dry_run"
    }

    public init(to: String, text: String) {
        self.dryRun = true
        self.to = to
        self.text = text
    }
}

public struct ICloudDryRunCalendarAdd: Codable, Equatable, Sendable {
    public let dryRun: Bool
    public let title: String
    public let start: String
    public let end: String
    public let calendar: String?

    enum CodingKeys: String, CodingKey {
        case title, start, end, calendar
        case dryRun = "dry_run"
    }

    public init(title: String, start: String, end: String, calendar: String?) {
        self.dryRun = true
        self.title = title
        self.start = start
        self.end = end
        self.calendar = calendar
    }
}

public struct ICloudDryRunReminderWrite: Codable, Equatable, Sendable {
    public let dryRun: Bool
    public let action: String
    public let id: String?
    public let title: String?
    public let list: String?
    public let due: String?
    public let done: Bool?

    enum CodingKeys: String, CodingKey {
        case action, id, title, list, due, done
        case dryRun = "dry_run"
    }

    public init(action: String, id: String? = nil, title: String? = nil, list: String? = nil, due: String? = nil, done: Bool? = nil) {
        self.dryRun = true
        self.action = action
        self.id = id
        self.title = title
        self.list = list
        self.due = due
        self.done = done
    }
}

public struct ICloudDryRunNoteAdd: Codable, Equatable, Sendable {
    public let dryRun: Bool
    public let title: String
    public let folder: String
    public let bodyLength: Int

    enum CodingKeys: String, CodingKey {
        case title, folder
        case dryRun = "dry_run"
        case bodyLength = "body_length"
    }

    public init(title: String, folder: String, bodyLength: Int) {
        self.dryRun = true
        self.title = title
        self.folder = folder
        self.bodyLength = bodyLength
    }
}
